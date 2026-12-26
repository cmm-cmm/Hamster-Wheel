<?php

declare(strict_types=1);

/**
 * Self-checking tests for the worker's request reconstruction.
 *
 * The repository deliberately does not vendor a Laravel application, so this
 * covers the part that can be tested without one: cookie parsing, multipart
 * splitting, PHP-style field names, and the Content-Disposition grammar. A
 * stub UploadedFile is declared before the module is loaded, which is enough
 * because the module only names the class at call time.
 *
 * Run directly: php fixtures/php-worker/laravel_request_test.php
 * Exit status 0 means every case passed.
 */

namespace Illuminate\Http {
    /** Records the arguments the worker would hand to Laravel. */
    class UploadedFile
    {
        public function __construct(
            public string $path,
            public string $originalName,
            public ?string $mimeType = null,
            public ?int $error = null,
            public bool $test = false
        ) {}

        public function contents(): string
        {
            return $this->path === '' ? '' : (string) file_get_contents($this->path);
        }
    }

    class Request
    {
        public function __construct(
            public array $query = [],
            public array $request = [],
            public array $attributes = [],
            public array $cookies = [],
            public array $files = [],
            public array $server = [],
            public mixed $content = null
        ) {}
    }
}

namespace {
    require __DIR__ . '/laravel_request.php';

    $failures = 0;
    $checks = 0;

    function check(string $what, mixed $actual, mixed $expected): void
    {
        global $failures, $checks;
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

    // --- cookies ---------------------------------------------------------
    check(
        'cookies are split, trimmed and url-decoded',
        hamster_parse_cookies('a=1; b=two%20words;c=; flag'),
        ['a' => '1', 'b' => 'two words', 'c' => '', 'flag' => '']
    );
    check(
        'a cookie value keeps its own equals signs',
        hamster_parse_cookies('token=abc=def=='),
        ['token' => 'abc=def==']
    );

    check(
        'cookie names are not decoded',
        hamster_parse_cookies('__Host-id=real; %5F%5FHost-id=other'),
        ['__Host-id' => 'real', '%5F%5FHost-id' => 'other']
    );
    check('the first of two cookies with one name counts', hamster_parse_cookies('a=1; a=2; b; b=3'), ['a' => '1', 'b' => '']);
    check('a plus sign in a cookie value is kept', hamster_parse_cookies('t=a+b%2Bc%20d'), ['t' => 'a+b+c d']);

    $built = hamster_build_request([
        'http_version' => 'HTTP/1.0',
        'scheme' => 'http',
        'peer_addr' => '127.0.0.2',
        'peer_port' => 43210,
        'local_addr' => '127.0.0.1',
        'local_port' => 8080,
        'method' => 'POST',
        'uri' => '/submit?q=two%20words',
        'query' => 'q=two%20words',
        'headers' => [
            ['content-type', 'application/x-www-form-urlencoded'],
            ['cookie', 'session=abc%3Ddef; theme=dark'],
            ['x-review', 'present'],
            ['host', 'example.test:8080'],
        ],
        'body' => 'name=Alice+Example&nested%5Ba%5D=1',
    ]);
    check('the request builder populates the query bag', $built->query, ['q' => 'two words']);
    check('the request builder populates the form bag', $built->request, [
        'name' => 'Alice Example',
        'nested' => ['a' => '1'],
    ]);
    check('the request builder populates the cookie bag', $built->cookies, [
        'session' => 'abc=def',
        'theme' => 'dark',
    ]);
    check('the request builder preserves the raw body', $built->content, 'name=Alice+Example&nested%5Ba%5D=1');
    check('the request builder maps content type to the SAPI key', $built->server['CONTENT_TYPE'], 'application/x-www-form-urlencoded');
    check('the request builder maps ordinary headers to HTTP keys', $built->server['HTTP_X_REVIEW'], 'present');
    check('the request builder preserves the HTTP version', $built->server['SERVER_PROTOCOL'], 'HTTP/1.0');
    check('the request builder maps the immediate peer address', $built->server['REMOTE_ADDR'], '127.0.0.2');
    check('the request builder maps the immediate peer port', $built->server['REMOTE_PORT'], '43210');
    check('the request builder maps the local address', $built->server['SERVER_ADDR'], '127.0.0.1');
    check('the request builder maps the local port', $built->server['SERVER_PORT'], '8080');
    check('the request builder keeps the effective authority', $built->server['HTTP_HOST'], 'example.test:8080');
    check('SERVER_NAME is the effective hostname without its port', $built->server['SERVER_NAME'], 'example.test');
    check('cleartext requests use the http scheme', $built->server['REQUEST_SCHEME'], 'http');
    check('cleartext requests do not set HTTPS', $built->server['HTTPS'], 'off');

    // The scheme comes from the connection. A client-supplied forwarding
    // header stays an ordinary header; trusting it is application policy.
    $secure = hamster_build_request([
        'http_version' => 'HTTP/1.1',
        'scheme' => 'https',
        'peer_addr' => '127.0.0.2',
        'peer_port' => 43210,
        'local_addr' => '127.0.0.1',
        'local_port' => 8443,
        'method' => 'GET',
        'uri' => '/secure',
        'query' => '',
        'headers' => [
            ['host', 'example.test:8443'],
            ['x-forwarded-proto', 'http'],
        ],
        'body' => '',
    ]);
    check('TLS requests use the https scheme', $secure->server['REQUEST_SCHEME'], 'https');
    check('TLS requests set HTTPS on', $secure->server['HTTPS'], 'on');
    check('TLS requests keep the local TLS port', $secure->server['SERVER_PORT'], '8443');
    $forged = hamster_build_request([
        'http_version' => 'HTTP/1.1',
        'scheme' => 'http',
        'peer_addr' => '127.0.0.2',
        'peer_port' => 43210,
        'local_addr' => '127.0.0.1',
        'local_port' => 8080,
        'method' => 'GET',
        'uri' => '/',
        'query' => '',
        'headers' => [
            ['host', 'example.test'],
            ['x-forwarded-proto', 'https'],
            ['forwarded', 'proto=https'],
            ['proxy', 'http://203.0.113.9'],
        ],
        'body' => '',
    ]);
    check('a forged forwarding scheme does not change REQUEST_SCHEME', $forged->server['REQUEST_SCHEME'], 'http');
    check('a forged forwarding scheme does not set HTTPS', $forged->server['HTTPS'], 'off');
    check('a forged forwarding scheme stays an ordinary header', $forged->server['HTTP_X_FORWARDED_PROTO'], 'https');
    check('a Proxy header sets no HTTP_PROXY', array_key_exists('HTTP_PROXY', $forged->server), false);
    check('an IPv6 effective authority yields an unbracketed SERVER_NAME', hamster_authority_hostname('[2001:db8::1]:8080'), '2001:db8::1');

    // --- field names -----------------------------------------------------
    $target = hamster_nest_fields(
        ['plain', 'a[b]', 'a[c][d]', 'list[]', 'list[]', 'rows[][name]', 'rows[][name]'],
        ['v', 'v2', 'v3', 'first', 'second', 'r0', 'r1']
    );
    check('nested field names match parse_str', $target, [
        'plain' => 'v',
        'a' => ['b' => 'v2', 'c' => ['d' => 'v3']],
        'list' => ['first', 'second'],
        'rows' => [['name' => 'r0'], ['name' => 'r1']],
    ]);

    $malformed = hamster_nest_fields(['broken['], ['v']);
    check('an unterminated bracket follows parse_str normalization', $malformed, ['broken_' => 'v']);

    foreach (['a.b', 'space name', 'n.d[e.f]', 'a[b]ignored'] as $phpName) {
        $actual = hamster_nest_fields([$phpName], ['v']);
        parse_str(rawurlencode($phpName) . '=v', $expected);
        check("field name {$phpName} matches parse_str", $actual, $expected);
    }

    $object = new stdClass();
    check('a value keeps its type and identity', hamster_nest_fields(['o[x]'], [$object]), ['o' => ['x' => $object]]);
    check('a later scalar or array takes over a name', hamster_nest_fields(['a', 'a[]', 'b[c]', 'b'], ['1', '2', '3', '4']), [
        'a' => ['2'],
        'b' => '4',
    ]);
    check('no fields make no array entries', hamster_nest_fields([], []), []);

    // --- input limits ----------------------------------------------------
    // Frameworks turn warnings into exceptions. Input a client sends must not
    // raise one here, where no request handling could catch it.
    set_error_handler(static function (int $level, string $message): never {
        throw new ErrorException($message, 0, $level);
    });
    $level = (int) ini_get('max_input_nesting_level');
    $many = (int) ini_get('max_input_vars') + 200;
    $flat = implode('&', array_map(static fn (int $n): string => "v{$n}={$n}", range(1, $many)));
    check('variables past max_input_vars are dropped', count(hamster_parse_str($flat)), $many - 200);
    check('a name nested past the limit is dropped', hamster_parse_str('a' . str_repeat('[x]', $level + 1) . '=1&b=2'), ['b' => '2']);
    check('a multipart name nested past the limit is dropped', hamster_nest_fields(
        ['a' . str_repeat('[a]', 300000), 'b'],
        ['1', '2']
    ), ['b' => '2']);
    check('a full list index drops the next append', hamster_nest_fields(['a[9223372036854775807]', 'a[]'], ['1', '2']), [
        'a' => [9223372036854775807 => '1'],
    ]);
    $raised = null;
    try {
        trigger_error('still the application\'s');
    } catch (ErrorException $error) {
        $raised = $error->getMessage();
    }
    check('the application\'s error handler is back afterwards', $raised, 'still the application\'s');
    restore_error_handler();
    check('a malformed request is answered 400', hamster_refuse_request(new HamsterBadRequest('x'), 'test')[0], 400);
    check('a field no message can hold is answered 400', hamster_refuse_request(new InvalidArgumentException('x'), 'test')[0], 400);
    check('a request the server cannot build is answered 500', hamster_refuse_request(new RuntimeException('x'), 'test')[0], 500);

    // --- content disposition --------------------------------------------
    check(
        'name and filename are read from a quoted disposition',
        hamster_content_disposition('form-data; name="avatar"; filename="my photo.png"'),
        ['name' => 'avatar', 'filename' => 'my photo.png']
    );
    check(
        'a field without a filename reports no filename at all',
        hamster_content_disposition('form-data; name="note"'),
        ['name' => 'note']
    );
    check(
        'an empty filename is present, which is how an empty file input looks',
        hamster_content_disposition('form-data; name="slot"; filename=""'),
        ['name' => 'slot', 'filename' => '']
    );
    check(
        'filename* does not masquerade as filename',
        hamster_content_disposition("form-data; name=\"f\"; filename*=UTF-8''a.txt"),
        ['name' => 'f']
    );

    // --- boundaries ------------------------------------------------------
    check(
        'a quoted boundary is unquoted',
        hamster_multipart_boundary('multipart/form-data; boundary="a-b-c"'),
        'a-b-c'
    );
    check(
        'a boundary is found after other parameters',
        hamster_multipart_boundary('multipart/form-data; charset=utf-8; boundary=xyz'),
        'xyz'
    );
    check(
        'a missing boundary is reported as missing',
        hamster_multipart_boundary('multipart/form-data'),
        null
    );

    // --- whole bodies ----------------------------------------------------
    $boundary = 'B';
    $binary = "line\r\nwith\x00nulls\xff and --B-ish text";
    $body = "--B\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhello\r\n"
        . "--B\r\nContent-Disposition: form-data; name=\"meta[a]\"\r\n\r\nnested\r\n"
        . "--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n"
        . "Content-Type: application/octet-stream\r\n\r\n{$binary}\r\n"
        . "--B\r\nContent-Disposition: form-data; name=\"slot\"; filename=\"\"\r\n\r\n\r\n"
        . "--B--\r\n";

    [$parameters, $files] = hamster_parse_multipart($body, "multipart/form-data; boundary={$boundary}");
    check('multipart fields become request parameters', $parameters, [
        'note' => 'hello',
        'meta' => ['a' => 'nested'],
    ]);
    check('every file part becomes an upload', array_keys($files), ['file', 'slot']);
    check('a file part keeps its bytes exactly', $files['file']->contents(), $binary);
    check('a file part keeps the client name', $files['file']->originalName, 'a.bin');
    check('a file part keeps the client type', $files['file']->mimeType, 'application/octet-stream');
    check('an upload is built in test mode', $files['file']->test, true);
    check('an upload reports no error', $files['file']->error, UPLOAD_ERR_OK);
    check('an empty file input is UPLOAD_ERR_NO_FILE', $files['slot']->error, UPLOAD_ERR_NO_FILE);
    check('an empty file input has no path', $files['slot']->path, '');

    $looksLikeClosingDelimiter = "alpha\r\n--B--not-a-close\r\nomega";
    $body = "--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"boundary.bin\"\r\n"
        . "Content-Type: application/octet-stream\r\n\r\n{$looksLikeClosingDelimiter}\r\n"
        . "--B--\r\n";
    [, $filesWithBoundaryPrefix] = hamster_parse_multipart(
        $body,
        'multipart/form-data; boundary=B'
    );
    check(
        'a boundary prefix with an invalid suffix remains file content',
        $filesWithBoundaryPrefix['file']->contents(),
        $looksLikeClosingDelimiter
    );

    $temporaries = hamster_upload_temporaries();
    check('one temporary exists per real upload', count($temporaries), 2);
    hamster_discard_uploads();
    check('cleanup removes every temporary', is_file($temporaries[0]), false);
    check('cleanup empties the list', hamster_upload_temporaries(), []);

    $locked = tempnam(sys_get_temp_dir(), 'hamster-locked-upload-');
    if ($locked === false) {
        throw new RuntimeException('cannot create upload cleanup failure probe');
    }
    $paths = &hamster_upload_temporaries();
    $paths[] = $locked;
    $cleanupRejected = null;
    try {
        hamster_discard_uploads(static fn (string $path): bool => false);
    } catch (RuntimeException $error) {
        $cleanupRejected = $error->getMessage();
    }
    check(
        'an upload deletion failure makes cleanup fail closed',
        $cleanupRejected,
        'failed to remove 1 upload temporary file(s)'
    );
    check('failed upload cleanup retains ownership for retry', hamster_upload_temporaries(), [$locked]);
    hamster_discard_uploads();
    check('a retried upload cleanup removes the file', is_file($locked), false);

    // An empty preamble and a CRLF-prefixed first delimiter are both legal.
    [$parameters] = hamster_parse_multipart(
        "preamble\r\n--B\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\n1\r\n--B--\r\n",
        'multipart/form-data; boundary=B'
    );
    check('a preamble before the first delimiter is ignored', $parameters, ['x' => '1']);

    $rejected = null;
    try {
        hamster_parse_multipart('whatever', 'multipart/form-data');
    } catch (HamsterBadRequest $error) {
        $rejected = $error->getMessage();
    }
    check('a multipart body without a boundary is rejected', $rejected, 'multipart/form-data without a boundary');

    $rejected = null;
    try {
        hamster_parse_multipart(
            "--B\r\nno header terminator\r\n--B--\r\n",
            'multipart/form-data; boundary=B'
        );
    } catch (HamsterBadRequest $error) {
        $rejected = $error->getMessage();
    }
    check('a part without a header block is rejected', $rejected, 'multipart part has no header block');

    $rejected = null;
    try {
        hamster_parse_multipart(
            "--B\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\n1",
            'multipart/form-data; boundary=B'
        );
    } catch (HamsterBadRequest $error) {
        $rejected = $error->getMessage();
    }
    check(
        'a multipart body without its closing boundary is rejected',
        $rejected,
        'multipart body has no closing boundary'
    );

    hamster_discard_uploads();

    if ($failures > 0) {
        fwrite(STDERR, "{$failures} of {$checks} checks failed\n");
        exit(1);
    }
    fwrite(STDOUT, "{$checks} checks passed\n");
}
