<?php

declare(strict_types=1);

/** Standalone checks for process_state.php; needs no application. */

require __DIR__ . '/process_state.php';

$checks = 0;
$failures = 0;
function check(string $name, mixed $actual, mixed $expected): void
{
    global $checks, $failures;
    $checks++;
    if ($actual !== $expected) {
        $failures++;
        fwrite(STDERR, "FAIL {$name}: got " . var_export($actual, true) . ', expected ' . var_export($expected, true) . "\n");
    }
}

/** @return array<string, mixed> */
function process_state(): array
{
    return [
        'max_execution_time' => ini_get('max_execution_time'),
        'memory_limit' => ini_get('memory_limit'),
        'error_reporting' => error_reporting(),
        'locale' => setlocale(LC_ALL, '0'),
        'timezone' => date_default_timezone_get(),
        'directory' => getcwd(),
        'umask' => umask(),
        'encoding' => function_exists('mb_internal_encoding') ? mb_internal_encoding() : null,
        'xml errors' => function_exists('libxml_get_errors') ? count(libxml_get_errors()) : 0,
        'xml internal' => function_exists('libxml_use_internal_errors') ? libxml_use_internal_errors() : null,
        'last error' => error_get_last(),
    ];
}

// Nothing may be printed before a session starts.
ob_start();
ini_set('session.save_path', sys_get_temp_dir());
ini_set('session.use_cookies', '0');
ini_set('memory_limit', '64M');
date_default_timezone_set('Asia/Ho_Chi_Minh');
error_clear_last();
$baseline = process_state();
$process = new HamsterProcessState('test worker');
$process->restore();
check('an unchanged process stays as it is', process_state(), $baseline);

for ($request = 1; $request <= 2; $request++) {
    set_time_limit(1);
    ini_set('memory_limit', '96M');
    ini_set('precision', '7');
    error_reporting(E_ERROR);
    setlocale(LC_ALL, 'C');
    setlocale(LC_CTYPE, 'C.UTF-8', 'en_US.UTF-8', 'English_United States.1252');
    date_default_timezone_set('Pacific/Honolulu');
    chdir(sys_get_temp_dir());
    umask(0o077);
    if (function_exists('mb_internal_encoding')) {
        mb_internal_encoding('ISO-8859-1');
    }
    if (function_exists('simplexml_load_string')) {
        libxml_use_internal_errors(true);
        simplexml_load_string('<broken');
    }
    @trigger_error('from this request');
    session_start();
    check("request {$request} starts with an empty session", $_SESSION, []);
    $_SESSION['user'] = 'this client';
    $process->restore();
    check("request {$request} leaves nothing behind", process_state(), $baseline);
    check("request {$request}: session closed", session_status(), PHP_SESSION_NONE);
    check("request {$request}: session data forgotten", $_SESSION, []);
    check("request {$request}: session id forgotten", session_id(), '');
}
check('other settings are the application\'s', ini_get('precision'), '7');

// The timer set_time_limit(1) started has to be gone: this ends the process
// with a fatal error if it is not.
$until = microtime(true) + 1.6;
while (microtime(true) < $until) {
    hash('sha256', 'spin');
}

ob_end_clean();
if ($failures > 0) {
    fwrite(STDERR, "{$failures} of {$checks} checks failed\n");
    exit(1);
}
fwrite(STDOUT, "{$checks} checks passed\n");
